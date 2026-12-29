# The record of what Bcode puts on a computer that somebody already had, for POSIX shells.
#
# `$me` is the computer that puts it, `$my_name` what people call that one, and `$older` is set when it
# put things there before there was a record. Scripts that use this run with `set -e`. Bash 3.2, which is the
# `sh` of macOS, goes on all the same after a subshell or a loop in a pipe that failed, so these say it.
#
# Four rules hold for all that is put here, whatever it is:
#
# * The record names a thing and its owner before it is here, and until it is really gone. So all of it is
#   made in the record first, and what it will be is noted before it goes to its place.
# * What is neither as it was before nor as Bcode put it is the owner's. It is never overwritten or removed
#   without a copy beside it, or in the record until `clear` puts that beside it, and this is told.
# * A record is closed only after a look that nothing of this computer is left in it.
# * A file is replaced by another one that is made beside it, so that there is always all of one of them.
#
# `$P` has:
#
#   owners/ID             the name of each computer that put something here
#   things/KEY/path       a file, by its whole path
#   things/KEY/0001-ID/   one layer for each computer that put something in its place, the last on top:
#                         `before` is what comes back, and absent when that is nothing; `older-N` what was
#                         there before that; `sums` tells what this computer put, or is about to, with
#                         `none` for no file; `secrets` has the secrets in it, and `own` those that the
#                         owner had there anyway; `new-to-owner` says that there was no file at first, and
#                         `settled` that all is undone but for a secret in what the owner made of it
#   things/KEY/text-TAG/  lines added to a file of the owner's, with `who` needs them. `0001` and so on have
#                         the file without them and with them, as `pre` and `post`. While all of the file
#                         is replaced, they are taken out of it, and `out` says so
#   program/              Bcode itself, with `who` needs it
#   directories           those that were made, with who made them
#   sessions/ID           the sessions that were started from there
#   notes/ID              what its own scripts did, which nobody can undo
#   claude.json           the layers of Claude Code's settings, which `claude.rs` keeps
#   claude-out            the settings out of which these layers are taken for now
#   device-ID             an identity at the auth broker that is not in use yet
#   older                 what probably came from Bcode before there was this record
#   tmp                   what is being made. It goes with the script that makes it
umask 077
d="$HOME/.config/bcode/machine"
P="$d/put"
T="$P/tmp"
lock="$HOME/.bcode-machine-lock"
lib="$HOME/.local/lib/bcode"
bin="$HOME/.local/bin/bcode"
scrap=

there() { [ -e "$1" ] || [ -L "$1" ]; }
say() { printf '%s\t%s\n' "$1" "$2"; }

# Where the links that begin at $1 lead.
real() {
    at=$1 hops=0
    while [ -L "$at" ] && [ $hops -lt 40 ]; do
        to=$(readlink "$at")
        case $to in /*) at=$to ;; *) at=${at%/*}/$to ;; esac
        hops=$((hops + 1))
    done
    printf %s "$at"
}
hosts=$(real "${GH_CONFIG_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/gh}/hosts.yml")

sum_of() {
    if [ -L "$1" ]; then echo "link $(readlink "$1")"
    elif [ -f "$1" ]; then cksum <"$1"
    elif [ -d "$1" ]; then echo "folder $(cd "$1" && find . ! -type d -exec cksum {} + 2>/dev/null | sort | cksum)"
    elif [ -e "$1" ]; then echo other
    else echo none; fi
}

has_line() { grep -qxF -e "$1" "$2" 2>/dev/null; }

# Move $1 to $2, on the same disk. A link to a directory is replaced, and not what it leads to.
place() {
    if [ -L "$2" ] && [ -d "$2" ]; then rm -f "$2"; fi
    mv -f "$1" "$2"
}

# Have the file $1 of the record be what is on standard input.
keep() {
    cat >"$1.part"
    place "$1.part" "$1"
}

# Delete the directory $1 of the record at once.
discard() {
    [ -d "$1" ] || return 0
    rm -rf "$T/gone"
    mkdir -p "$T"
    mv "$1" "$T/gone"
    rm -rf "$T/gone"
}

# The directories above $1 that are missing, the uppermost first.
missing_above() {
    one=${1%/*} all=
    while [ -n "$one" ] && [ ! -d "$one" ]; do
        all="$one
$all"
        one=${one%/*}
    done
    printf %s "$all"
}

# Make the directory that $1 goes into.
parents() {
    [ ! -d "${1%/*}" ] || return 0
    missing_above "$1" | while IFS= read -r one; do
        printf '%s\t%s\n' "$me" "$one" || exit 1
    done >>"$P/directories" || exit 1
    mkdir -p "${1%/*}"
}

# Have the file $1 contain what $2 does. It keeps its mode, and stays where a link leads to it.
replace() {
    target=$(real "$1")
    parents "$target"
    rm -f "$target.bcode-new"
    if [ -e "$target" ]; then
        cp -p "$target" "$target.bcode-new"
        if [ ! -w "$target.bcode-new" ]; then
            chmod u+w "$target.bcode-new"
            cat "$2" >"$target.bcode-new"
            chmod u-w "$target.bcode-new"
        else
            cat "$2" >"$target.bcode-new"
        fi
    else
        cat "$2" >"$target.bcode-new"
    fi
    mv -f "$target.bcode-new" "$target"
}

# Put a copy of $2 beside $1, unless $1 is the same or there is one.
keep_beside() {
    there "$2" || return 0
    copied=$(sum_of "$2")
    [ "$copied" != "$(sum_of "$1")" ] || return 0
    number=
    while there "$1.before-bcode$number"; do
        if [ "$(sum_of "$1.before-bcode$number")" = "$copied" ]; then
            say beside "$1.before-bcode$number"
            return 0
        fi
        number=$((${number:-1} + 1))
    done
    mkdir -p "${1%/*}"
    rm -rf "$1.bcode-new"
    cp -pPR "$2" "$1.bcode-new"
    mv "$1.bcode-new" "$1.before-bcode$number"
    say beside "$1.before-bcode$number"
}

# Do something so that its failure ends nothing else, and only makes `failed` another number than 0.
apart() {
    set +e
    (
        set -e
        "$@"
    )
    failed=$?
    set -e
}

# What an earlier Bcode, which kept no record, probably put here: a word for its kind, a tab, a path.
older_things() {
    # The directory alone may be from a run that was cut off since.
    if [ -z "$older" ] && [ -z "$(older_notes; ls "$d/sign-ins" 2>/dev/null)" ]; then return 0; fi
    {
        for list in config-sums home-sums; do
            case $list in config-sums) at="$HOME/.config/bcode" ;; *) at=$HOME ;; esac
            if [ -e "$d/$list" ]; then sed 's/^[^ ]* [^ ]* \.\///' "$d/$list"; fi |
                while IFS= read -r one; do printf 'file\t%s\n' "$at/$one"; done
        done
        if [ -e "$d/config-sum" ]; then printf 'file\t%s\n' "$HOME/.config/bcode/bcode.toml"; fi
        if [ -e "$d/files" ]; then
            while IFS= read -r one; do printf 'file\t%s\n' "$HOME/$one"; done <"$d/files"
        fi
        if [ -e "$d/gh" ]; then printf 'file\t%s\n' "$hosts"; fi
        printf 'file\t%s\n' "$HOME/.config/fish/conf.d/bcode-machine.fish"
        for one in auth-broker-device.json auth-broker-device.new.json; do
            printf 'file\t%s\n' "$HOME/.config/bcode/$one"
        done
    } | sort -u | while IFS='	' read -r kind one; do if there "$one"; then say "$kind" "$one"; fi; done
    for one in .gitconfig .profile .bash_profile .bash_login .zshenv; do
        if grep -qE 'bcode/machine/(gitconfig|environment)' "$HOME/$one" 2>/dev/null; then say lines "$HOME/$one"; fi
    done
    for one in "$d"/sign-ins/*; do
        if [ -d "$one" ] && [ ! -e "$one/owner" ]; then say sign-in "$one"; fi
    done
    one="${CLAUDE_CONFIG_DIR:-$HOME/.claude}/settings.json"
    if grep -qE "CLAUDE_CODE_OAUTH_TOKEN|'auth-broker' 'token'" "$one" 2>/dev/null; then say claude "$one"; fi
    if [ "$(readlink "$bin")" = ../lib/bcode/bcode ]; then say program "$lib"; fi
    if [ -n "$(older_notes)" ]; then say notes "$d"; fi
}

# Nobody else changes what Bcode has here from now on, for as long as this script runs. The lock is a
# link to its number and when it began, as that is made with all that it says at once. It is not in the
# record, which may not be there yet.
alone() {
    umask 077
    tries=0 free=0
    until ln -s "$$ $(began "$$")" "$lock" 2>/dev/null; do
        if there "$lock"; then
            free=0
            if end_dead_lock; then continue; fi
        else
            # Somebody may have ended just now, but not each time.
            free=$((free + 1))
            if [ $free -gt 3 ]; then
                echo "cannot write to $HOME" >&2
                exit 1
            fi
        fi
        tries=$((tries + 1))
        if [ $tries -gt 60 ]; then
            if [ -n "$holder" ] && ! is_running_still "$holder"; then echo "cannot write to $HOME" >&2
            else echo "another computer is changing what Bcode has here" >&2; fi
            exit 1
        fi
        sleep 1
    done
    trap 'set +e; rm -rf "$T"; [ -z "$scrap" ] || rm -rf "$scrap"; rm -f "$lock"' EXIT
    # What one that was killed was making.
    rm -rf "$T"
    if [ -d "$P" ]; then mkdir "$T"; fi
}

# When the process $1 began, in some words that stay the same.
began() {
    if [ -r "/proc/$1/stat" ]; then sed 's/.*) //' "/proc/$1/stat" 2>/dev/null | cut -d ' ' -f 20
    else LC_ALL=C TZ=UTC0 ps -o lstart= -p "$1" 2>/dev/null || :; fi
}

# Take the lock away when the one that made it has ended. Fails when it may still run, and when the lock
# cannot be taken away.
end_dead_lock() {
    holder=$(readlink "$lock" 2>/dev/null || :)
    if [ -z "$holder" ] || is_running_still "$holder"; then return 1; fi
    if ! mv -f "$lock" "$lock.$$" 2>/dev/null; then
        if [ "$(readlink "$lock" 2>/dev/null || :)" = "$holder" ]; then return 1; else return 0; fi
    fi
    # Somebody else may have taken it over just now.
    if [ "$(readlink "$lock.$$")" = "$holder" ]; then rm -f "$lock.$$"; else mv -f "$lock.$$" "$lock"; fi
}

# Whether the script that made the lock $1 still runs. Another program may have got the number of one that
# ended, and it tells when that began. Where nobody can say that, it can be any shell.
is_running_still() {
    pid=${1%% *}
    kill -0 "$pid" 2>/dev/null || return 1
    case $1 in *' '?*) if [ "${1#* }" = "$(began "$pid")" ]; then return 0; else return 1; fi ;; esac
    args=$(ps -o args= -p "$pid" 2>/dev/null || :)
    case ${args%% *} in *sh | busybox | */busybox | '') return 0 ;; esac
    return 1
}

# Begin to put something here.
open_record() {
    alone
    if [ ! -d "$P" ]; then
        # Told first, as nothing can tell it once something else is there.
        was=$(older_things)
        made=$(missing_above "$P/.")
        mkdir -p "$d"
        rm -rf "$P.new"
        mkdir -p "$P.new/owners" "$P.new/things" "$P.new/tmp"
        [ -z "$was" ] || printf '%s\n' "$was" >"$P.new/older"
        printf '%s\n' "$made" | while IFS= read -r one; do
            if [ -n "$one" ]; then printf '%s\t%s\n' "$me" "$one" || exit 1; fi
        done >"$P.new/directories" || exit 1
        printf '%s\n' "$my_name" >"$P.new/owners/$me"
        mv "$P.new" "$P"
    fi
    has_line "$my_name" "$P/owners/$me" || printf '%s\n' "$my_name" | keep "$P/owners/$me"
}

# Sets K to what is noted of the file $1, and with that `mine` and `top` to layers.
look_up() {
    K="$P/things/$(printf %s "$1" | cksum | tr ' ' -)"
    while [ -e "$K/path" ] && [ "$(cat "$K/path")" != "$1" ]; do K="${K}x"; done
    mine= top=
    for layer in "$K"/[0-9]*; do
        [ -d "$layer" ] || continue
        top=$layer
        case $layer in *-"$me") mine=$layer ;; esac
    done
}

# Forget the directory $1 of what was looked up, and the file when nothing else is noted of it.
drop() {
    discard "$1"
    for layer in "$K"/[0-9]* "$K"/text-*; do [ ! -d "$layer" ] || return 0; done
    discard "$K"
}

# Keep a copy of $2 as an older version in the layer $1.
add_older() {
    there "$2" || return 0
    copied=$(sum_of "$2") number=1
    while there "$1/older-$number"; do
        [ "$(sum_of "$1/older-$number")" != "$copied" ] || return 0
        number=$((number + 1))
    done
    rm -f "$1/older.part"
    cp -pPR "$2" "$1/older.part"
    place "$1/older.part" "$1/older-$number"
}

# Have the layer $1 put a copy of $2 back.
set_before() {
    rm -f "$1/before.part"
    cp -pPR "$2" "$1/before.part"
    place "$1/before.part" "$1/before"
}

# The layer above this computer's replaced what this one put. Now it has replaced what was there before
# that.
pass_on() {
    after=
    for layer in "$K"/[0-9]*; do
        if [ -n "$after" ]; then after=$layer; break; fi
        if [ "$layer" = "$mine" ]; then after=$layer; fi
    done
    covered=$(sum_of "$after/before")
    if [ "$covered" = "$(sum_of "$mine/before")" ]; then :
    elif has_line "$covered" "$mine/sums"; then
        if there "$mine/before"; then set_before "$after" "$mine/before"; else rm -f "$after/before"; fi
    else
        # The owner changed it meanwhile.
        add_older "$after" "$mine/before"
    fi
    for old in "$mine"/older-*; do add_older "$after" "$old"; done
}

# The words of the file $1 that look like secrets, one on each line, or all its lines when none does. Of
# the sign-ins of `gh`, which was first at $2, only its tokens.
secrets_in() {
    [ -f "$1" ] || return 0
    if [ "$2" = "$hosts" ]; then
        sed -n 's/.*oauth_token: *//p' "$1" | sort -u
        return 0
    fi
    words=$(LC_ALL=C tr -c 'A-Za-z0-9_+/=.~-' '\n' <"$1" |
        awk 'length($0) >= 32 || (length($0) >= 16 && /[0-9]/)' | sort -u)
    if [ -n "$words" ]; then printf '%s\n' "$words"
    else LC_ALL=C tr -c '[:print:]' '\n' <"$1" | sed '/^ *$/d' | sort -u; fi
}

# The lines on standard input that the file $1 does not have.
other_than() { if [ -s "$1" ]; then grep -vxF -f "$1" || :; else cat; fi; }

# Whether the file $1 has one of the secrets in $2.
has_secret() { [ -s "$2" ] && [ -f "$1" ] && LC_ALL=C grep -qF -f "$2" "$1"; }

# Lines and settings that Bcode adds to a file of the owner's have a record of their own. When all of the
# file is replaced, or comes back, they are none of what is compared and kept. So they are taken out of the
# file $1 first, which was looked up, and `add_back` adds them again.
take_out() {
    for step in "$K"/text-*; do
        [ -d "$step" ] && [ -e "$1" ] || continue
        take_lines "$1" "$step"
        if cmp -s "$T/text" "$1"; then continue; fi
        : >"$step/out"
        have_text "$1"
    done
    is_claude=
    [ ! -e "$1" ] || without_claude "$1"
    if [ -z "$is_claude" ] || cmp -s "$T/text" "$1"; then return 0; fi
    has_line "$1" "$P/claude-out" || printf '%s\n' "$1" >>"$P/claude-out"
    have_text "$1"
}

# Have the file $1 be `$T/text`, or be gone when that is empty and there was none.
have_text() {
    if [ ! -s "$T/text" ] && [ -n "$was_none" ]; then rm -f "$(real "$1")"; else replace "$1" "$T/text"; fi
}

# `claude.rs` defines this when there are such settings: when they are the file $1, it sets `is_claude`, and
# has `$T/text` be the file without them. It adds them again too.
without_claude() { :; }

# Lines that could not be undone and that only this computer needs, which `is_leaving`, stay out and noted.
add_back() {
    for step in "$K"/text-*; do
        [ -e "$step/out" ] || continue
        if [ -n "${is_leaving-}" ] && only_mine "$step"; then rm -f "$step/out"; continue; fi
        for version in "$step"/0*; do :; done
        size=0
        [ ! -e "$version/pre" ] || size=$(wc -c <"$version/pre" | tr -d ' ')
        if [ "$size" = 0 ] || head -c "$size" "$version/post" | cmp -s - "$version/pre"; then
            # Its last line may have got an end then.
            if [ "$size" != 0 ] && [ -n "$(tail -c 1 "$version/pre")" ]; then size=$((size + 1)); fi
            tail -c "+$((size + 1))" "$version/post" >"$T/lines"
            longer "$1"
            put_version "$T/longer" "$1" "$step"
        else
            echo "what Bcode had put between the lines of $1 is not in it until the next setup" >&2
        fi
        rm -f "$step/out"
    done
}

# Have the file $2 be a copy of $1, or be gone when that is empty, as one of the group $3. `$4` says that
# it is a `secret`.
put_file() {
    if [ -d "$2" ] && [ ! -L "$2" ]; then
        echo "$2 is a directory there, and a file is to take its place" >&2
        exit 1
    fi
    look_up "$2"
    take_out "$2"
    put_whole "$@"
    look_up "$2"
    add_back "$2"
}
put_whole() {
    now=$(sum_of "$2") new=none passed=
    [ -z "$1" ] || new=$(sum_of "$1")
    # The owner has the same. It stays theirs.
    if [ -z "$top" ] && [ "$now" = "$new" ]; then return 0; fi
    if [ -n "$mine" ] && [ "$mine" != "$top" ]; then
        passed=$(cat "$mine/secrets" 2>/dev/null || :)
        pass_on
        discard "$mine"
        mine=
    fi
    if [ -z "$mine" ]; then
        number=0
        if [ -n "$top" ]; then number=${top##*/}; number=${number%%-*}; fi
        number=$(printf %s "$number" | sed 's/^0*//')
        number=$(printf %04d $((${number:-0} + 1)))
        rm -rf "$K/new"
        mkdir -p "$K/new"
        has_line "$2" "$K/path" || printf %s "$2" | keep "$K/path"
        if [ "$now" = none ]; then : >"$K/new/new-to-owner"; else cp -pPR "$2" "$K/new/before"; fi
        [ -z "$passed" ] || printf '%s\n' "$passed" >"$K/new/secrets"
        if [ -n "${4-}" ]; then
            # What came from here or from another computer is not the owner's.
            cat "$K"/*/secrets 2>/dev/null | sort -u >"$T/theirs" || :
            secrets_in "$2" "$2" | other_than "$T/theirs" >"$K/new/own"
        fi
        : >"$K/new/sums"
        mine="$K/$number-$me"
        echo "$3" >"$K/new/group"
        mv "$K/new" "$mine"
    elif ! is_as_put "$2" && [ "$now" != "$(sum_of "$mine/before")" ]; then
        # The owner's version comes back later, and the one from before with it.
        add_older "$mine" "$mine/before"
        set_before "$mine" "$2"
    fi
    rm -f "$mine/settled"
    echo "$3" | keep "$mine/group"
    if [ -n "${4-}" ]; then
        {
            cat "$mine/secrets" 2>/dev/null || :
            secrets_in "$1" "$2" | other_than "$mine/own"
        } | sort -u | keep "$mine/secrets"
    fi
    { cat "$mine/sums"; echo "$new"; } | keep "$mine/sums"
    if [ "$new" = none ]; then rm -f "$2"
    else
        parents "$2"
        rm -f "$2.bcode-new"
        cp -pPR "$1" "$2.bcode-new"
        place "$2.bcode-new" "$2"
    fi
    echo "$new" | keep "$mine/sums"
    : >"$mine/fresh"
}

# Have the file $1 contain what is on standard input, as `put_file` does with a file.
put_here() {
    cat >"$T/here"
    put_file "$T/here" "$1" "$2" "${3-}"
    rm -f "$T/here"
}

# Whether a computer put the file $1 here.
is_put() { look_up "$1"; [ -n "$top" ]; }

# Whether the file $1 is as this computer put it. What is below `$d` is Bcode's alone, and `gh` writes its
# file anew without signing in anew. One that is not there has nothing of the owner's.
is_as_put() {
    now=$(sum_of "$1")
    if [ "$now" = none ] || has_line "$now" "$mine/sums"; then return 0; fi
    [ -f "$1" ] || return 1
    case $1 in "$d"/*) return 0 ;; esac
    [ "$1" = "$hosts" ] && [ -s "$mine/secrets" ] || return 1
    has=$(secrets_in "$1" "$1")
    [ -n "$has" ] && ! printf '%s\n' "$has" | grep -qvxF -f "$mine/secrets"
}

# Undo what this computer did to the file $1, and tell what became of it. It stays noted for as long as a
# secret from here is in what the owner made of it, which is `held` then.
undo() {
    look_up "$1"
    [ -n "$mine" ] || return 0
    # What is left of these is from other computers.
    take_out "$1"
    undo_whole "$1"
    look_up "$1"
    add_back "$1"
}
undo_whole() {
    if [ "$mine" != "$top" ]; then
        pass_on
        # What the owner made of it comes back with the one above.
        for old in "$after"/before "$after"/older-*; do
            if has_secret "$old" "$mine/secrets"; then
                say holds "$1"
                say held "$1"
                return 0
            fi
        done
        drop "$mine"
        return 0
    fi
    rm -f "$1.bcode-new"
    if [ -e "$mine/settled" ]; then :
    elif [ "$(sum_of "$1")" = "$(sum_of "$mine/before")" ]; then :
    elif is_as_put "$1"; then
        if there "$mine/before"; then
            mkdir -p "${1%/*}"
            cp -pPR "$mine/before" "$1.bcode-new"
            place "$1.bcode-new" "$1"
            say back "$1"
        else
            rm -f "$1"
            say gone "$1"
        fi
    else
        say changed "$1"
        keep_beside "$1" "$mine/before"
    fi
    for old in "$mine"/older-*; do keep_beside "$1" "$old"; done
    held=
    for old in "$1" "$1".before-bcode*; do
        if has_secret "$old" "$mine/secrets"; then held=1; say holds "$old"; fi
    done
    if [ -z "$held" ]; then
        drop "$mine"
        return 0
    fi
    say held "$1"
    # All else is done. What the owner does with it and the copies from now on is not undone again.
    : >"$mine/settled"
    : | keep "$mine/sums"
    rm -f "$mine/before" "$mine"/older-*
}

# Do $2 with each file of this computer that is of the group $1, or with those of all groups.
each_of() {
    for each in "$P"/things/*/[0-9]*-"$me"; do
        [ -d "$each" ] || continue
        if [ -z "$1" ] || has_line "$1" "$each/group"; then
            path=$(cat "${each%/*}/path")
            apart "$2" "$path"
            [ $failed = 0 ] || say failed "$path"
        fi
    done
}

# What this computer no longer puts here goes, once a run has told all that it does.
begin_group() { each_of "$1" not_fresh; }
not_fresh() { look_up "$1"; rm -f "$mine/fresh"; }
end_group() {
    each_of "$1" undo_unless_fresh >"$T/said"
    aloud
}
undo_unless_fresh() { look_up "$1"; [ -e "$mine/fresh" ] || undo "$1"; }

# Tell the person who puts something here what `undo` said into `$T/said`. Fails when it did.
aloud() {
    while IFS='	' read -r kind one; do
        case $kind in
        changed) echo "$one was changed there, so it stays" ;;
        beside) echo "what was there before Bcode came is in $one" ;;
        holds) echo "$one was changed there and still holds a credential from here" ;;
        failed) echo "$one could not be put back as it was" ;;
        renewed) echo "$one had a newer sign-in of the same account, which is taken away too" ;;
        esac
    done <"$T/said" >&2
    if grep -q '^failed' "$T/said"; then return 1; fi
}

# Prints the file $3 with the lines that $1 has where $2 has others. Fails when the lines of $2 are not
# there at all. The heading of a section stays when somebody has added to it since. When somebody changed
# what is between them, only those go that lead to Bcode.
without() {
    awk '
        n == 1 { a[++A] = $0; next }
        n == 2 { b[++B] = $0; next }
        { c[++C] = $0 }
        function heading(line) { return line ~ /^[ \t]*\[/ }
        END {
            while (p < A && p < B && a[p + 1] == b[p + 1]) p++
            while (s < A - p && s < B - p && a[A - s] == b[B - s]) s++
            size = B - s - p
            if (size < 1) exit 3
            for (i = C - size; i >= 0 && !found; i--) {
                for (k = 1; k <= size && c[i + k] == b[p + k]; k++);
                if (k > size) { found = 1; from = i + 1 }
            }
            if (found) {
                if (heading(b[p + 1]) && c[from + size] ~ /^[ \t]+[^ \t]/) { from++; size-- }
                for (i = 1; i < from; i++) print c[i]
                for (i = p + 1; i <= A - s; i++) print a[i]
                for (i = from + size; i <= C; i++) print c[i]
                exit
            }
            for (i = 1; i <= A; i++) own[a[i]] = 1
            for (i = p + 1; i <= B - s; i++) if (!(b[i] in own)) ours[b[i]] = 1
            for (i = 1; i <= C; i++) if ((c[i] in ours) && c[i] ~ /bcode/) { gone[i] = 1; any = 1 }
            if (!any) exit 3
            for (i = C; i >= 1; i--) {
                if (gone[i]) continue
                if ((c[i] in ours) && heading(c[i]) && (last == "" || heading(last))) { gone[i] = 1; continue }
                if (c[i] !~ /^[ \t]*$/) last = c[i]
            }
            for (i = 1; i <= C; i++) if (!gone[i]) print c[i]
        }' n=1 "$1" n=2 "$2" n=3 "$3"
}

# Have `$T/text` be the file $1 without the lines of the step $2, and set `was_none` when there was no such
# file before them.
take_lines() {
    was_none=
    cat "$1" >"$T/text"
    # The last ones first.
    for version in $(ls -r "$2" 2>/dev/null | grep '^[0-9]' || :); do
        pre="$2/$version/pre"
        [ -e "$pre" ] || { was_none=1; pre=/dev/null; }
        if cmp -s "$2/$version/post" "$T/text"; then
            cat "$pre" >"$T/text"
        elif without "$pre" "$2/$version/post" "$T/text" >"$T/less"; then
            # A last line without an end stays one.
            if [ -s "$T/text" ] && [ -n "$(tail -c 1 "$T/text")" ]; then
                printf %s "$(cat "$T/less")" >"$T/text"
            else
                cat "$T/less" >"$T/text"
            fi
        fi
    done
}

# Have the file $2 of the owner's be $1, which has other lines than before, that the tag $3 names.
put_text() {
    look_up "$2"
    step="$K/text-$3"
    if [ -e "$2" ] && cmp -s "$1" "$2"; then
        # Lines that were there without being noted are the owner's.
        [ ! -d "$step" ] || : >"$step/who/$me"
        return 0
    fi
    mkdir -p "$K"
    has_line "$2" "$K/path" || printf %s "$2" | keep "$K/path"
    mkdir -p "$step/who"
    : >"$step/who/$me"
    put_version "$1" "$2" "$step"
}

# The same with the step $3, whoever needs it.
put_version() {
    rm -rf "$T/version"
    mkdir "$T/version"
    cat "$1" >"$T/version/post"
    if [ -e "$2" ]; then
        take_lines "$2" "$3"
        if [ -s "$T/text" ] || [ -z "$was_none" ]; then cat "$T/text" >"$T/version/pre"; fi
    fi
    number=$(ls "$3" | sed -n 's/^0*\([1-9][0-9]*\)$/\1/p' | tail -n 1)
    number=$(printf %04d $((${number:-0} + 1)))
    mv "$T/version" "$3/$number"
    replace "$2" "$3/$number/post"
    for version in "$3"/0*; do [ "$version" = "$3/$number" ] || discard "$version"; done
}

# Add the lines on standard input to the end of the file $1, which the tag $2 names, unless $3 is in it.
add_lines() {
    cat >"$T/lines"
    if grep -qF -e "$3" "$1" 2>/dev/null; then
        look_up "$1"
        [ ! -d "$K/text-$2" ] || : >"$K/text-$2/who/$me"
        return 0
    fi
    longer "$1"
    put_text "$T/longer" "$1" "$2"
}

# Have `$T/longer` be the file $1 with `$T/lines` at its end.
longer() {
    {
        if [ -s "$1" ]; then
            cat "$1"
            # Else the first of these would become a part of its last one.
            [ -z "$(tail -c 1 "$1")" ] || echo
        fi
        cat "$T/lines"
    } >"$T/longer"
}

# Whether no other computer needs the step $1.
only_mine() {
    for one in "$1"/who/*; do
        if [ -e "$one" ] && [ "$one" != "$1/who/$me" ]; then return 1; fi
    done
}

# Take the lines of the step $2 out of the file $1, unless another computer needs them.
undo_text() {
    [ -e "$2/who/$me" ] || return 0
    look_up "$1"
    if ! only_mine "$2"; then
        rm -f "$2/who/$me"
        return 0
    fi
    rm -f "$(real "$1").bcode-new"
    if [ -e "$1" ]; then
        take_lines "$1" "$2"
        if [ ! -s "$T/text" ] && [ -n "$was_none" ]; then
            rm -f "$(real "$1")"
            say lines "$1"
        elif ! cmp -s "$T/text" "$1"; then
            replace "$1" "$T/text"
            say lines "$1"
        fi
        case $2 in *-broker) ours='auth-broker' ;; *) ours='bcode/machine/(gitconfig|environment)' ;; esac
        if grep -qE "$ours" "$1" 2>/dev/null && ! grep -qE "$ours" "$pre"; then say changed "$1"; fi
    fi
    drop "$2"
}

# The same with all of them, or with those that the tag $1 names.
undo_texts() {
    for each in "$P"/things/*/text-*; do
        [ -d "$each" ] || continue
        case $each in *"/text-${1-}"*) ;; *) continue ;; esac
        path=$(cat "${each%/*}/path")
        apart undo_text "$path" "$each"
        [ $failed = 0 ] || say failed "$path"
    done
}

# Unpack an archive on standard input into `$T/in`, and list its files in `$T/sent`.
unpack() {
    rm -rf "$T/in"
    mkdir "$T/in"
    if [ -n "${1-1}" ]; then
        tar -xpf - -C "$T/in"
        chmod -R u+w "$T/in"
    fi
    (cd "$T/in" && find . ! -type d | sed 's/^\.\///') >"$T/sent" || exit 1
}

# What was sent, as `cksum` tells it. Later this tells what was changed here.
sums_sent() { (cd "$T/in" && while IFS= read -r f; do cksum "./$f"; done) <"$T/sent"; }

# Prints which file has what was at $1 before Bcode put anything there.
first_of() {
    look_up "$1"
    first=$1
    if [ -n "$top" ]; then
        for layer in "$K"/[0-9]*; do break; done
        if [ -e "$layer/new-to-owner" ]; then first=/dev/null
        elif there "$layer/older-1"; then first="$layer/older-1"
        else first="$layer/before"; fi
    fi
    printf %s "$first"
}

# Put Bcode's configuration here from an archive on standard input. Without $1 there is none.
put_configuration() {
    c="$HOME/.config/bcode"
    unpack "$1"
    begin_group config
    listed=
    if [ -f "$T/in/AGENTS.md" ]; then
        # The owner's own instructions, as they were at first, stay in front of those that are sent.
        # An earlier Bcode kept them in a file, or noted that there were none.
        own=$(first_of "$d/AGENTS.md")
        if [ ! -s "$own" ] && ! has_line AGENTS.md "$(first_of "$d/config-files")"; then
            own=$(first_of "$c/AGENTS.md")
        fi
        if [ -s "$own" ]; then
            { cat "$own"; echo; cat "$T/in/AGENTS.md"; } >"$T/instructions"
            mv "$T/instructions" "$T/in/AGENTS.md"
        fi
        listed=AGENTS.md
    fi
    while IFS= read -r f; do put_file "$T/in/$f" "$c/$f" config; done <"$T/sent"
    if [ -s "$T/sent" ]; then sums_sent | put_here "$d/config-sums" config; else absent "$d/config-sums" config; fi
    if [ -n "$listed" ]; then echo "$listed" | put_here "$d/config-files" config; else absent "$d/config-files" config; fi
    for f in config-sum AGENTS.md; do absent "$d/$f" config; done
    end_group config
}

# Put files into the home directory from an archive on standard input.
put_home_files() {
    unpack
    while IFS= read -r f; do put_file "$T/in/$f" "$HOME/$f" files; done <"$T/sent"
    sums_sent | put_here "$d/home-sums" files
}

# Have the file $1 of an earlier Bcode, which kept no record, not be in use. It comes back with `clear`,
# which asks for it. What another computer put stays, and what this one did goes with its group.
absent() {
    look_up "$1"
    if [ -z "$top" ]; then
        if there "$1"; then put_file "" "$1" "$2"; fi
    elif [ "$mine" = "$top" ] && [ ! -e "$mine/fresh" ] && there "$mine/before"; then put_file "" "$1" "$2"; fi
}

# All credentials and Git's settings are put anew next, each with `put_here` and `add_lines`.
begin_credentials() {
    begin_group credentials
    # An earlier Bcode listed where it put them.
    if [ -e "$d/files" ] && ! is_put "$d/files"; then
        while IFS= read -r f; do is_put "$HOME/$f" || absent "$HOME/$f" credentials; done <"$d/files"
    fi
    forget_earlier_github
}
end_credentials() {
    for f in gh files gitconfig git-credential environment environment.fish; do absent "$d/$f" credentials; done
    for f in "$d"/credentials/*; do absent "$f" credentials; done
    end_group credentials
}

# Have `gh` not use the sign-in that it got from an earlier Bcode, which kept no record.
forget_earlier_github() {
    if [ ! -e "$d/gh" ] || [ ! -s "$d/credentials/github" ]; then return 0; fi
    if is_put "$d/gh" || is_put "$d/credentials/github" || is_put "$hosts"; then return 0; fi
    ! grep -qF -e "$(cat "$d/credentials/github")" "$hosts" 2>/dev/null || absent "$hosts" credentials
}

# Sign `gh` in with the file on standard input, unless somebody did here.
sign_gh_in() {
    cat >"$T/hosts"
    look_up "$hosts"
    if [ -n "$mine" ] && [ "$mine" = "$top" ]; then
        if ! is_as_put "$hosts"; then
            : >"$mine/fresh"
            echo "$hosts was changed there, so \`gh\` there does not get another sign-in" >&2
            return 0
        fi
    elif [ -z "$top" ] && [ -s "$hosts" ]; then return 0
    fi
    put_file "$T/hosts" "$hosts" credentials secret
    : | put_here "$d/gh" credentials
}

# Take the sign-in to GitHub from here back.
undo_github() {
    for f in "$hosts" "$d/gh" "$d/credentials/github"; do undo "$f"; done >"$T/said"
    aloud
    forget_earlier_github
    for f in "$d/gh" "$d/credentials/github"; do absent "$f" credentials; done
}

# Use the new identity at the auth broker.
use_identity() {
    put_file "$P/device-$me" "$HOME/.config/bcode/auth-broker-device.json" broker secret
    rm -f "$P/device-$me"
}

# Run a program that changes the settings of Git and Claude Code. It only gets copies, as nobody can tell
# before what it will write. Those of Claude Code are on standard input, and then in
# `$T/stage/claude/settings.json`. Git may be too old to be told of another file but by its `HOME`.
on_copies() {
    stage="$T/stage"
    rm -rf "$stage"
    mkdir -p "$stage/bin" "$stage/claude"
    cat >"$stage/claude/settings.json"
    [ -s "$stage/claude/settings.json" ] || rm -f "$stage/claude/settings.json"
    look_up "$HOME/.gitconfig"
    if [ -e "$HOME/.gitconfig" ]; then
        take_lines "$HOME/.gitconfig" "$K/text-broker"
        cat "$T/text" >"$stage/.gitconfig"
        cat "$T/text" >"$stage/before"
    fi
    git=$(command -v git || :)
    if [ -n "$git" ]; then
        printf '%s\n' '#!/bin/sh' \
            'HOME="$BCODE_STAGE" GIT_CONFIG_GLOBAL="$BCODE_STAGE/.gitconfig" exec "$BCODE_GIT" "$@"' >"$stage/bin/git"
        chmod 700 "$stage/bin/git"
    fi
    BCODE_STAGE="$stage" BCODE_GIT="$git" PATH="$stage/bin:$PATH" CLAUDE_CONFIG_DIR="$stage/claude" "$@" </dev/null >&2
    if [ ! -e "$stage/.gitconfig" ] || cmp -s "$stage/.gitconfig" "$stage/before"; then
        undo_texts broker >"$T/said"
        aloud
    else
        put_text "$stage/.gitconfig" "$HOME/.gitconfig" broker
    fi
}

undo_identity() {
    rm -f "$P/device-$me"
    undo_texts broker
    each_of broker undo
}

# Something that nobody can undo was done here, which $1 says.
note() {
    mkdir -p "$P/notes"
    has_line "$1" "$P/notes/$me" || printf '%s\n' "$1" >>"$P/notes/$me"
}

# Note the session that these words of Bcode's say was started.
note_session() {
    session=$(printf '%s\n' "$1" | sed -n 's/.*"session_id": *"\([0-9a-f-]*\)".*/\1/p' | head -n 1)
    [ -n "$session" ] || return 0
    mkdir -p "$P/sessions"
    printf '%s\n' "$session" >>"$P/sessions/$me"
}

# Note that Bcode is installed next. Until it is in place, it is in `$lib.$me.` and some letters.
begin_program() {
    if [ ! -d "$P/program" ]; then
        rm -rf "$T/program"
        mkdir -p "$T/program/who"
        [ ! -e "$HOME/.local/state/bcode" ] || : >"$T/program/had-state"
        [ ! -e "$HOME/.cache/bcode" ] || : >"$T/program/had-cache"
        [ "$(readlink "$bin")" != ../lib/bcode/bcode ] || : >"$T/program/had-link"
        : >"$T/program/sums"
        : >"$T/program/who/$me"
        mv "$T/program" "$P/program"
    fi
    : >"$P/program/who/$me"
    # Bcode makes the last two itself, for what it notes and what it fetched.
    for f in .local/bin .local/lib .local/state .cache; do parents "$HOME/$f/bcode"; done
}

# Delete the Bcode that is here. It is out of its place at once.
retire() {
    there "$lib" || return 0
    rm -rf "$lib.$me.out"
    mv "$lib" "$lib.$me.out"
    rm -rf "$lib.$me.out"
}

# Have Bcode be the directory $1.
place_program() {
    begin_program
    g="$P/program"
    new=$(sum_of "$1") now=$(sum_of "$lib")
    if [ "$now" != none ] && ! has_line "$now" "$g/sums"; then
        # The owner's. The last one of theirs comes back.
        if there "$g/lib"; then
            number=1
            while there "$g/older-$number"; do number=$((number + 1)); done
            mv "$g/lib" "$g/older-$number"
        fi
        : >"$g/had-lib"
        mv "$lib" "$g/lib"
        now=none
    fi
    { cat "$g/sums"; echo "$new"; } | keep "$g/sums"
    [ "$now" = none ] || retire
    mv "$1" "$lib"
    echo "$new" | keep "$g/sums"
    [ "$(readlink "$bin")" != ../lib/bcode/bcode ] || return 0
    if there "$bin"; then
        if there "$g/link"; then keep_beside "$bin" "$g/link" >"$T/said"; aloud; fi
        rm -f "$g/link.part"
        cp -pPR "$bin" "$g/link.part"
        place "$g/link.part" "$g/link"
    fi
    rm -f "$bin.bcode-new"
    ln -s ../lib/bcode/bcode "$bin.bcode-new"
    place "$bin.bcode-new" "$bin"
}

# This computer uses the Bcode that another one, or an earlier run, put here.
use_program() {
    if [ -d "$P/program" ] && [ "$(command -v bcode)" -ef "$lib/bcode" ]; then : >"$P/program/who/$me"; fi
}

# Whether a Bcode runs here in the background.
is_running() {
    for one in "$HOME"/.local/state/bcode/daemons/*.json; do
        [ -e "$one" ] || continue
        pid=$(sed -n 's/.*"pid" *: *\([0-9][0-9]*\).*/\1/p' "$one" | head -n 1)
        [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null || continue
        case $(ps -o args= -p "$pid" 2>/dev/null || :) in *bcode* | '') return 0 ;; esac
    done
    return 1
}

undo_program() {
    g="$P/program"
    [ -e "$g/who/$me" ] || return 0
    rm -rf "$lib.$me".*
    for one in "$g"/who/*; do
        [ "$one" = "$g/who/$me" ] || {
            rm -f "$g/who/$me"
            say shared "$lib"
            return 0
        }
    done
    # One may have begun since they were stopped.
    if is_running; then say running "$lib"; return 0; fi
    now=$(sum_of "$lib") newer=
    if [ "$now" = none ] || has_line "$now" "$g/sums"; then
        retire
        if there "$g/lib"; then
            parents "$lib"
            mv "$g/lib" "$lib"
            say back "$lib"
        elif [ "$now" != none ]; then say gone "$lib"; fi
    elif there "$g/lib" || [ ! -e "$g/had-lib" ]; then
        # The owner has another one here since.
        newer=1
        say changed "$lib"
        if there "$g/lib"; then set_aside "$g/lib"; fi
    fi
    for one in "$g"/older-*; do if there "$one"; then set_aside "$one"; fi; done
    rm -f "$bin.bcode-new"
    if [ -z "$newer" ] && { [ "$(readlink "$bin")" = ../lib/bcode/bcode ] || ! there "$bin"; }; then
        if there "$g/link"; then
            parents "$bin"
            cp -pPR "$g/link" "$bin.bcode-new"
            place "$bin.bcode-new" "$bin"
        elif [ ! -e "$g/had-link" ]; then rm -f "$bin"; fi
    elif there "$g/link"; then keep_beside "$bin" "$g/link"; fi
    # What Bcode makes again by itself, unless there is another one here now. Everything else is somebody's.
    state="$HOME/.local/state/bcode"
    hash -r 2>/dev/null || :
    found=$(command -v bcode || :)
    if [ -z "$newer" ] && { [ -z "$found" ] || [ "$found" = "$bin" ]; }; then
        if [ ! -e "$g/had-state" ]; then
            rm -rf "$state/daemon-images" "$state/daemon-image-leases" "$state/daemons" "$state/executable-digests" "$state/derived" "$state/logs"
            rmdir "$state" 2>/dev/null || :
        fi
        [ -e "$g/had-cache" ] || rm -rf "$HOME/.cache/bcode"
    fi
    discard "$g"
}

# Put the Bcode in the directory $1 of the record beside the one that is here.
set_aside() {
    number=
    while there "$lib.before-bcode$number"; do number=$((${number:-1} + 1)); done
    mv "$1" "$lib.before-bcode$number"
    say beside "$lib.before-bcode$number"
}

# Undo all but sign-ins, Claude Code's settings, sessions and Bcode itself. Secrets go first.
undo_files() {
    is_leaving=1
    each_of credentials undo
    undo_identity
    undo_texts
    each_of "" undo
    rmdir "$d/credentials" 2>/dev/null || :
}

# What the record still has of this computer.
what_is_left() {
    for one in "$P"/things/*/[0-9]*-"$me" "$P"/things/*/text-*/who/"$me"; do
        there "$one" || continue
        case $one in */who/*) one=${one%/*/*} ;; esac
        cat "${one%/*}/path"
        echo
    done
    [ ! -e "$P/program/who/$me" ] || printf '%s\n' "$lib"
    [ ! -e "$P/device-$me" ] || printf '%s\n' "$P/device-$me"
    for one in "$d"/sign-ins/*; do if has_line "$me" "$one/owner"; then printf '%s\n' "$one"; fi; done
    if grep -qF "\"$me\"" "$P/claude.json" 2>/dev/null; then echo "the settings of Claude Code"; fi
}

# Close the record of this computer, unless something of it is left. The last one leaves nothing.
leave() {
    if [ ! -d "$P" ]; then
        # The first one was cut off while it began.
        made=$(cut -f 2- "$P.new/directories" 2>/dev/null | sort -ru)
        rm -rf "$P.new"
        rmdir "$d" 2>/dev/null || :
        empty_ones
        return 0
    fi
    what_is_left | sort -u >"$T/left"
    if [ -s "$T/left" ]; then
        while IFS= read -r one; do say left "$one"; done <"$T/left"
        return 0
    fi
    next=
    for one in "$P"/owners/*; do if [ -e "$one" ] && [ "$one" != "$P/owners/$me" ]; then next=${one##*/}; fi; done
    if [ -n "$next" ]; then
        awk -F '\t' -v me="$me" -v next_one="$next" -v OFS='\t' '$1 == me { $1 = next_one } { print }' \
            "$P/directories" | keep "$P/directories"
        rm -f "$P/sessions/$me" "$P/notes/$me"
        rm -f "$P/owners/$me"
        return 0
    fi
    rmdir "$d/sign-ins" "$d/credentials" 2>/dev/null || :
    made=$(cut -f 2- "$P/directories" 2>/dev/null | sort -ru)
    empty_ones
    if [ -s "$P/older" ]; then
        # Whoever puts something here later begins with the same doubt.
        : | keep "$P/directories"
        rm -rf "$P/sessions" "$P/notes" "$P/claude.json" "$P/claude-out"
        rm -f "$P/owners/$me"
        return 0
    fi
    rm -rf "$P"
    empty_ones
}
empty_ones() {
    printf '%s\n' "$made" | while IFS= read -r one; do
        if [ -n "$one" ]; then rmdir "$one" 2>/dev/null || :; fi
    done
}

# Tell what the record has of this computer, and who else put something here.
tell_record() {
    # One that was killed may be the last one that was here.
    end_dead_lock || :
    for f in "$P"/owners/*; do
        [ -e "$f" ] || continue
        if [ "${f##*/}" = "$me" ]; then say mine "$my_name"; else say other "$(cat "$f")"; fi
    done
    for f in sessions notes; do
        [ ! -e "$P/$f/$me" ] || while IFS= read -r one; do say "$f" "$one"; done <"$P/$f/$me"
    done
    tell_older
}

# What is left of what an earlier Bcode probably put here, unless a record tells more of it now.
tell_older() {
    if [ -e "$P/older" ]; then cat "$P/older"; elif [ ! -d "$P" ]; then older_things; fi |
        while IFS='	' read -r kind f; do
            case $kind in
            file)
                there "$f" && ! is_put "$f" || continue
                # It kept what the owner had there.
                if [ "$f" = "$HOME/.config/bcode/AGENTS.md" ] && [ -e "$d/AGENTS.md" ]; then kind=instructions; fi ;;
            lines)
                look_up "$f"
                grep -qE 'bcode/machine/(gitconfig|environment)' "$f" 2>/dev/null &&
                    [ ! -d "$K/text-include" ] && [ ! -d "$K/text-environment" ] || continue ;;
            sign-in) [ -d "$f" ] && [ ! -e "$f/owner" ] || continue ;;
            claude) grep -qE "CLAUDE_CODE_OAUTH_TOKEN|'auth-broker' 'token'" "$f" 2>/dev/null || continue ;;
            program) [ -e "$f" ] && [ ! -d "$P/program" ] || continue ;;
            notes) [ -n "$(older_notes)" ] || continue ;;
            esac
            say "older-$kind" "$f"
        done
}

older_notes() {
    find "$d" \( -path "$P" -o -path "$P.new" -o -path "$d/sign-ins" \) -prune -o ! -type d -print 2>/dev/null |
        while IFS= read -r f; do is_put "$f" || printf '%s\n' "$f"; done
}

# Delete one thing of an earlier Bcode, of the kind $1 and with the path $2, as the user said.
forget_older() {
    # There may be no record.
    [ -d "$P" ] || T=$(mktemp -d "$HOME/.bcode-machine.XXXXXX")
    case $1 in
    file) rm -f "$2" ;;
    instructions)
        replace "$2" "$d/AGENTS.md"
        rm -f "$d/AGENTS.md" ;;
    lines)
        printf '[include]\n\tpath = ~/.config/bcode/machine/gitconfig\n' >"$T/lines"
        without /dev/null "$T/lines" "$2" >"$T/less" || cat "$2" >"$T/less"
        grep -vE 'bcode/machine/(gitconfig|environment)' "$T/less" >"$T/text" || :
        replace "$2" "$T/text" ;;
    sign-in)
        take_back "$2" >"$T/said"
        aloud ;;
    program)
        if [ "$(readlink "$bin")" = ../lib/bcode/bcode ]; then rm -f "$bin"; fi
        rm -rf "$2" ;;
    notes)
        # That one is the owner's.
        if [ -f "$d/AGENTS.md" ] && ! is_put "$d/AGENTS.md"; then
            keep_beside "$HOME/.config/bcode/AGENTS.md" "$d/AGENTS.md"
        fi
        older_notes | while IFS= read -r f; do rm -f "$f" || exit 1; done || exit 1
        rmdir "$d/credentials" "$d/sign-ins" "$d" 2>/dev/null || : ;;
    esac
}

# Keep in mind only what is left of that.
renew_older() {
    [ -e "$P/older" ] || return 0
    tell_older | sed 's/^older-//; s/^instructions/file/' | keep "$P/older"
    if [ -s "$P/older" ] || [ -n "$(ls "$P/owners")" ]; then return 0; fi
    # Nobody has anything here any more.
    rm -rf "$P"
    rmdir "$d/sign-ins" "$d/credentials" 2>/dev/null || :
    rmdir "$d" "${d%/*}" 2>/dev/null || :
}

# Run the script $2 of the sign-in in the directory $1.
run_of() {
    SIGN_IN_DIRECTORY="$1/files" BROKER_DEVICE="$HOME/.config/bcode/auth-broker-device.json" \
        sh "$1/$2" </dev/null >&2
}

# Take back the sign-in in the directory $1 with its own script, which lists files that were changed since
# in `files/kept`, and those with a newer sign-in of the same account, which are gone, in `files/gone`.
# While one of them has a secret of it, or of an earlier one that was in its place, it is `held` and stays
# noted.
take_back() {
    rm -f "$1/files/kept"
    if [ -e "$1/remove" ]; then run_of "$1" remove; fi
    if [ -e "$1/files/gone" ]; then
        sort -u "$1/files/gone" >"$T/gone-too"
        while IFS= read -r one; do say renewed "$one"; done <"$T/gone-too"
    fi
    rm -rf "$T/held"
    mkdir "$T/held"
    cat "$1/files/kept" "$1/held/paths" 2>/dev/null | sort -u >"$T/changed" || :
    if [ -s "$T/changed" ]; then
        {
            cat "$1/held/secrets" 2>/dev/null || :
            for one in "$1"/files/*; do
                # These only tell of paths.
                case ${one##*/} in
                kept | gone | placed | made | data | *.placed | *.made) ;;
                *) secrets_in "$one" "$one" ;;
                esac
            done
        } | sort -u >"$T/held/secrets"
        while IFS= read -r one; do
            if has_secret "$one" "$T/held/secrets"; then
                say holds "$one"
                printf '%s\n' "$one" >>"$T/held/paths"
            elif there "$one"; then say changed "$one"; fi
        done <"$T/changed"
    fi
    if [ -s "$T/held/paths" ]; then say held "$1"; else discard "$1"; fi
}

# Place the sign-in $1 from an archive on standard input, and give it the mark $2. It takes the place of
# another one of its name, whoever placed that. It comes with its owner noted in it.
place_sign_in() {
    unpack
    s="$d/sign-ins/$1"
    parents "$s"
    if [ -d "$s.next" ] && [ ! -d "$s" ]; then mv "$s.next" "$s"; fi
    if [ -d "$s" ]; then
        take_back "$s" >"$T/said"
        aloud
        # What is still to be told of it goes over to the new one, before it goes.
        if [ -d "$s" ]; then mv "$T/held" "$T/in/$1/held"; fi
    fi
    discard "$s.next"
    mv "$T/in/$1" "$s.next"
    discard "$s"
    mv "$s.next" "$s"
    # Not in a condition, where the shell would go on after a failure.
    apart run_of "$s" place
    if [ $failed != 0 ]; then
        take_back "$s" >"$T/said"
        aloud
        exit 1
    fi
    printf '%s\n' "$2" | keep "$s/mark"
}

# Take the sign-in $1 back when it is from here. An earlier version did not note that.
undo_sign_in() {
    s="$d/sign-ins/$1"
    [ -d "$s" ] || return 0
    if [ -e "$s/owner" ] && ! has_line "$me" "$s/owner"; then return 0; fi
    # What stays of it is no sign-in any more.
    rm -f "$s/mark"
    take_back "$s" >"$T/said"
    aloud
}

undo_sign_ins() {
    for each in "$d"/sign-ins/*; do
        has_line "$me" "$each/owner" || continue
        apart take_back "$each"
        [ $failed = 0 ] || say failed-sign-in "${each##*/}"
    done
}

# These sessions, one word each, are deleted.
forget_sessions() {
    for f in "$@"; do
        { grep -vxF -e "$f" "$P/sessions/$me" || :; } | keep "$P/sessions/$me"
    done
}
