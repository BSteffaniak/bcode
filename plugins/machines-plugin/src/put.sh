# The record of what Bcode puts on a computer that somebody already had, for POSIX shells.
#
# Everything is noted before its first byte is written: what, by which computer, and what was there
# before. `$me` is the computer that puts it, `$my_name` what people call that one, and `$older` is set
# when it put things there before there was a record. Scripts that use this run with `set -e`.
#
#   owners/ID             the name of each computer that put something here
#   things/KEY/path       a file, by its whole path
#   things/KEY/0001-ID/   one layer for each computer that put something in its place, the last on top:
#                         `before` is what it replaced, and absent when that was nothing; `sum` tells
#                         what it put, and is absent until all of it is written
#   things/KEY/text-TAG/  lines added to a file of the owner's: `pre` and `post` are the file without
#                         and with them, `who` has the computers that need them
#   program/              Bcode itself, with who needs it
#   directories           those that were made, with who made them
#   sessions/ID           the sessions that were started from there
#   notes/ID              what its own scripts did, which nobody can undo
#   claude.json           the layers of Claude Code's settings, which `claude.rs` keeps
#   older                 what probably came from Bcode before there was this record
d="$HOME/.config/bcode/machine"
P="$d/put"
hosts="${GH_CONFIG_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/gh}/hosts.yml"
umask 077

there() { [ -e "$1" ] || [ -L "$1" ]; }
say() { printf '%s\t%s\n' "$1" "$2"; }

sum_of() {
    if [ -L "$1" ]; then echo "link $(readlink "$1")"
    elif [ -f "$1" ]; then cksum <"$1"
    else echo none; fi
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
    missing_above "$1" | while IFS= read -r one; do printf '%s\t%s\n' "$me" "$one"; done >>"$P/directories"
    mkdir -p "${1%/*}"
}

# What an earlier Bcode, which kept no record, probably put here: a word for its kind, a tab, a path.
older_things() {
    [ -n "$older" ] || [ -d "$d" ] || return 0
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
    if [ "$(readlink "$HOME/.local/bin/bcode")" = ../lib/bcode/bcode ]; then say program "$HOME/.local/lib/bcode"; fi
    if [ -d "$d" ]; then say notes "$d"; fi
}

# Begin to put something here. Nobody else does so meanwhile, as long as this script runs.
open_record() {
    if [ ! -d "$P" ]; then
        # Told first, as nothing can tell it once something else is there.
        was=$(older_things)
        made=$(missing_above "$P/.")
        mkdir -p "$d"
        rm -rf "$P.new"
        mkdir -p "$P.new/owners" "$P.new/things"
        [ -z "$was" ] || printf '%s\n' "$was" >"$P.new/older"
        printf '%s\n' "$made" | while IFS= read -r one; do
            if [ -n "$one" ]; then printf '%s\t%s\n' "$me" "$one"; fi
        done >"$P.new/directories"
        mv "$P.new" "$P"
    fi
    alone
    printf '%s\n' "$my_name" >"$P/owners/$me"
}

alone() {
    tries=0
    until mkdir "$P/lock" 2>/dev/null; do
        holder=$(cat "$P/lock/pid" 2>/dev/null || :)
        if [ -n "$holder" ] && ! kill -0 "$holder" 2>/dev/null; then rm -rf "$P/lock"; continue; fi
        tries=$((tries + 1))
        if [ $tries -gt 60 ]; then
            echo "another computer is changing what Bcode has here" >&2
            exit 1
        fi
        sleep 1
    done
    echo $$ >"$P/lock/pid"
    trap 'rm -rf "$P/lock"' EXIT
}

# Sets K to what is noted of the file $1, and with that `mine` and `top` to layers.
look_up() {
    K="$P/things/$(printf %s "$1" | cksum | tr ' ' -)"
    while [ -e "$K/path" ] && [ "$(cat "$K/path")" != "$1" ]; do K="${K}x"; done
    mine= top=
    for one in "$K"/[0-9]*; do
        [ -d "$one" ] || continue
        top=$one
        case $one in *-"$me") mine=$one ;; esac
    done
}

# Take out the layer $1, which is not the uppermost: the next one replaced what this one did.
take_out() {
    after=
    for one in "$K"/[0-9]*; do
        if [ -n "$after" ]; then after=$one; break; fi
        if [ "$one" = "$1" ]; then after=$one; fi
    done
    if [ ! -e "$1/sum" ] || [ "$(sum_of "$after/before")" = "$(cat "$1/sum")" ]; then
        if there "$1/before"; then mv -f "$1/before" "$after/before"; else rm -f "$after/before"; fi
    fi
    rm -rf "$1"
}

# Note that the file $1 is replaced or deleted next, as one of the group $2. What the owner made of
# what was put here before comes back later, unless $3 says that it is the `first` that does.
begin() {
    look_up "$1"
    now=$(sum_of "$1")
    if [ -n "$mine" ] && [ "$mine" = "$top" ]; then
        if [ -e "$mine/sum" ] && [ "$now" != none ] && [ "$now" != "$(cat "$mine/sum")" ] && [ "${3-}" != first ]; then
            rm -f "$mine/before.new"
            cp -pP "$1" "$mine/before.new"
            mv -f "$mine/before.new" "$mine/before"
        fi
        rm -f "$mine/sum"
    else
        [ -z "$mine" ] || take_out "$mine"
        number=0
        if [ -n "$top" ]; then number=${top##*/}; number=${number%%-*}; fi
        number=$(printf %s "$number" | sed 's/^0*//')
        number=$(printf %04d $((${number:-0} + 1)))
        rm -rf "$K/new"
        mkdir -p "$K/new"
        printf %s "$1" >"$K/path"
        [ "$now" = none ] || cp -pP "$1" "$K/new/before"
        mv "$K/new" "$K/$number-$me"
        mine="$K/$number-$me"
    fi
    echo "$2" >"$mine/group"
    : >"$mine/fresh"
}

# All of the file $1 is written, or it is deleted.
end() {
    look_up "$1"
    [ -n "$mine" ] || return 0
    rm -f "$mine/tokens"
    if [ "$1" = "$hosts" ] && [ -f "$1" ]; then
        sed -n 's/.*oauth_token: *//p' "$1" | sort -u >"$mine/tokens"
    fi
    now=$(sum_of "$1")
    echo "$now" >"$mine/sum"
    # What is as it was before is the owner's, unless it was another computer that put it here.
    [ "$(sum_of "$mine/before")" = "$now" ] || return 0
    for one in "$K"/[0-9]*; do [ "$one" = "$mine" ] || return 0; done
    [ "$now" = none ] || restore "$1"
    drop
}

# Put the file $1 back as it was before, with its mode too.
restore() {
    mkdir -p "${1%/*}"
    rm -f "$1.bcode-new"
    cp -pP "$mine/before" "$1.bcode-new"
    mv -f "$1.bcode-new" "$1"
}

# Whether another computer than this one put the file $1 here, or this one does.
is_put() { look_up "$1"; [ -n "$top" ]; }

# Forget this computer's layer of what was looked up.
drop() {
    rm -rf "$mine"
    for one in "$K"/[0-9]* "$K"/text-*; do [ ! -d "$one" ] || return 0; done
    rm -rf "$K"
}

# Put the file $1 in the place of $2, as one of the group $3.
put_file() {
    begin "$2" "$3" "${4-}"
    parents "$2"
    rm -f "$2"
    mv -f "$1" "$2"
    end "$2"
}

# Whether the file $1 is still as this computer put it. What is below `$d` is Bcode's alone, and `gh`
# writes its file anew without signing in anew.
is_as_put() {
    [ -e "$mine/sum" ] || return 0
    now=$(sum_of "$1")
    [ "$now" != none ] && [ "$now" != "$(cat "$mine/sum")" ] || return 0
    case $1 in "$d"/*) return 0 ;; esac
    [ -s "$mine/tokens" ] && [ -f "$1" ] || return 1
    has=$(sed -n 's/.*oauth_token: *//p' "$1" | sort -u)
    [ -n "$has" ] && ! printf '%s\n' "$has" | grep -qvxF -f "$mine/tokens"
}

# Undo what this computer did to the file $1, and tell what became of it.
undo() {
    look_up "$1"
    [ -n "$mine" ] || return 0
    if [ "$mine" != "$top" ]; then
        take_out "$mine"
        return 0
    fi
    now=$(sum_of "$1")
    if is_as_put "$1"; then
        if ! there "$mine/before"; then
            if [ "$now" != none ]; then rm -f "$1"; say gone "$1"; fi
        else
            restore "$1"
            [ "$(sum_of "$mine/before")" = "$now" ] || say back "$1"
        fi
    elif there "$mine/before" && [ "$(sum_of "$mine/before")" != "$now" ]; then
        beside="$1.before-bcode" number=
        while there "$beside$number"; do number=$((${number:-1} + 1)); done
        cp -pP "$mine/before" "$beside$number"
        say beside "$1"
    elif ! there "$mine/before"; then
        say changed "$1"
    fi
    drop
}

# Do $2 with each file of this computer that is of the group $1, or with those of all groups.
each_of() {
    for each in "$P"/things/*/[0-9]*-"$me"; do
        [ -d "$each" ] || continue
        if [ -z "$1" ] || [ "$(cat "$each/group")" = "$1" ]; then "$2" "$(cat "${each%/*}/path")"; fi
    done
}

# What this computer no longer puts here, since a run began in which it told all that it does.
begin_group() { each_of "$1" not_fresh; }
not_fresh() { look_up "$1"; rm -f "$mine/fresh"; }
end_group() { each_of "$1" undo_unless_fresh >/dev/null; }
undo_unless_fresh() { look_up "$1"; [ -e "$mine/fresh" ] || undo "$1"; }

# Prints the file $3 without the lines that $2 has and $1 has not. Fails when they are not there as
# they were. The heading of a section stays when somebody has added to it since.
without() {
    awk '
        n == 1 { a[++A] = $0; next }
        n == 2 { b[++B] = $0; next }
        { c[++C] = $0 }
        END {
            while (p < A && p < B && a[p + 1] == b[p + 1]) p++
            while (s < A - p && s < B - p && a[A - s] == b[B - s]) s++
            size = B - s - p
            for (i = C - size; i >= 0 && !found; i--) {
                for (k = 1; k <= size && c[i + k] == b[p + k]; k++);
                if (k > size) { found = 1; from = i + 1 }
            }
            if (!found || size < 1) exit 3
            if (b[p + 1] ~ /^\[/ && c[from + size] ~ /^[ \t]+[^ \t]/) { from++; size-- }
            for (i = 1; i <= C; i++) if (i < from || i >= from + size) print c[i]
        }' n=1 "$1" n=2 "$2" n=3 "$3"
}

# Note that lines may be added to the file $1 next, which the tag $2 names.
begin_text() {
    look_up "$1"
    step="$K/text-$2"
    if [ -d "$step" ] && [ ! -e "$step/post" ] && [ -e "$1" ]; then cat "$1" >"$step/post"; fi
    if [ -d "$step" ] && [ -e "$1" ]; then
        pre="$step/pre"
        [ -e "$pre" ] || pre=/dev/null
        if without "$pre" "$step/post" "$1" >/dev/null; then
            : >"$step/who/$me"
            return 0
        fi
    fi
    rm -rf "$K/new"
    mkdir -p "$K/new/who"
    printf %s "$1" >"$K/path"
    if [ -d "$step" ]; then cp "$step"/who/* "$K/new/who"; rm -rf "$step"; fi
    : >"$K/new/who/$me"
    [ ! -e "$1" ] || cat "$1" >"$K/new/pre"
    mv "$K/new" "$step"
}

# They are written, unless they were there already without being noted, which makes them the owner's.
end_text() {
    look_up "$1"
    step="$K/text-$2"
    [ ! -e "$step/post" ] || return 0
    [ ! -e "$1" ] || cat "$1" >"$step/post"
    if [ ! -e "$step/post" ] || { [ -e "$step/pre" ] && cmp -s "$step/pre" "$step/post"; }; then
        rm -rf "$step"
        rmdir "$K" 2>/dev/null || { [ -n "$top" ] || rm -rf "$K"; }
    fi
}

# Put Bcode's configuration here from an archive on standard input. Without $1 there is none.
put_configuration() {
    c="$HOME/.config/bcode"
    in="$P/in"
    rm -rf "$in"
    mkdir "$in"
    if [ -n "$1" ]; then
        tar -xpf - -C "$in"
        chmod -R u+w "$in"
    fi
    begin_group config
    listed=
    if [ -f "$in/AGENTS.md" ]; then
        # The owner's own instructions stay in front of those that are sent.
        look_up "$c/AGENTS.md"
        own="$c/AGENTS.md"
        if [ -n "$top" ]; then
            for own in "$K"/[0-9]*; do break; done
            own="$own/before"
        elif [ -e "$d/AGENTS.md" ]; then own="$d/AGENTS.md"
        elif grep -qxF AGENTS.md "$d/config-files" 2>/dev/null; then own=/dev/null; fi
        if [ -s "$own" ]; then
            { cat "$own"; echo; cat "$in/AGENTS.md"; } >"$P/instructions"
            mv "$P/instructions" "$in/AGENTS.md"
        fi
        listed=AGENTS.md
    fi
    (cd "$in" && find . ! -type d | sed 's/^\.\///') >"$P/sent"
    for f in config-files config-sum config-sums AGENTS.md; do begin "$d/$f" config; done
    rm -f "$d/config-files" "$d/config-sum" "$d/config-sums" "$d/AGENTS.md"
    while IFS= read -r f; do
        if [ "$f" = AGENTS.md ]; then first=first; else first=; fi
        put_file "$in/$f" "$c/$f" config "$first"
    done <"$P/sent"
    if [ -s "$P/sent" ]; then
        (cd "$c" && while IFS= read -r f; do cksum "./$f"; done) <"$P/sent" >"$d/config-sums"
    fi
    if [ -n "$listed" ]; then echo "$listed" >"$d/config-files"; fi
    for f in config-files config-sum config-sums AGENTS.md; do end "$d/$f"; done
    end_group config
    rm -rf "$in" "$P/sent"
}

# Put files into the home directory from an archive on standard input.
put_home_files() {
    in="$P/in"
    rm -rf "$in"
    mkdir "$in"
    tar -xpf - -C "$in"
    chmod -R u+w "$in"
    (cd "$in" && find . ! -type d | sed 's/^\.\///') >"$P/sent"
    while IFS= read -r f; do put_file "$in/$f" "$HOME/$f" files; done <"$P/sent"
    # Later this tells what was changed here.
    begin "$d/home-sums" files
    (cd "$HOME" && while IFS= read -r f; do cksum "./$f"; done) <"$P/sent" >"$d/home-sums"
    end "$d/home-sums"
    rm -rf "$in" "$P/sent"
}

# Note that all credentials and Git's settings are replaced next. The words are the names of those that
# are written, which nobody else may have meanwhile.
begin_credentials() {
    begin_group credentials
    for f in gh files gitconfig git-credential environment environment.fish; do begin "$d/$f" credentials; done
    for f in "$d"/credentials/*; do if there "$f"; then begin "$f" credentials; fi; done
    for f in "$@"; do begin "$d/credentials/$f" credentials; done
    begin "$hosts" credentials
}

# One of them goes into the file $1. What its owner had there before the first time comes back.
begin_target() {
    begin "$1" credentials first
    parents "$1"
}

end_credentials() {
    each_of credentials end_if_fresh
    end_group credentials
}
end_if_fresh() { look_up "$1"; [ ! -e "$mine/fresh" ] || end "$1"; }

# Login shells and Git read lines that lead to what Bcode has.
begin_include() { begin_text "$HOME/.gitconfig" include; }
end_include() { end_text "$HOME/.gitconfig" include; }
begin_environment() {
    for f in .profile .bash_profile .bash_login .zshenv; do begin_text "$HOME/$f" environment; done
    if command -v fish >/dev/null; then begin_target "$HOME/.config/fish/conf.d/bcode-machine.fish"; fi
}
end_environment() { for f in .profile .bash_profile .bash_login .zshenv; do end_text "$HOME/$f" environment; done; }

# Another sign-in to GitHub takes the place of the one from here.
begin_github() {
    for f in "$hosts" "$d/gh" "$d/credentials/github"; do begin "$f" credentials; done
}
end_github() { for f in "$hosts" "$d/gh" "$d/credentials/github"; do end "$f"; done; }

# This computer's identity at the auth broker, and who asks the broker with it.
begin_identity() {
    for f in auth-broker-device.json auth-broker-device.new.json; do begin "$HOME/.config/bcode/$f" broker first; done
}
end_identity() { for f in auth-broker-device.json auth-broker-device.new.json; do end "$HOME/.config/bcode/$f"; done; }
undo_identity() {
    look_up "$HOME/.gitconfig"
    [ ! -d "$K/text-broker" ] || undo_text "$HOME/.gitconfig" "$K/text-broker"
    each_of broker undo
}

# Something that nobody can undo was done here, which $1 says.
note() {
    mkdir -p "$P/notes"
    grep -qxF -e "$1" "$P/notes/$me" 2>/dev/null || printf '%s\n' "$1" >>"$P/notes/$me"
}

# Note the session that these words of Bcode's say was started.
note_session() {
    session=$(printf '%s\n' "$1" | sed -n 's/.*"session_id": *"\([0-9a-f-]*\)".*/\1/p' | head -n 1)
    [ -n "$session" ] || return 0
    mkdir -p "$P/sessions"
    printf '%s\n' "$session" >>"$P/sessions/$me"
}

# Take lines away that no computer needs any more, from the file $1 whose step is $2.
undo_text() {
    [ -e "$2/who/$me" ] || return 0
    rm -f "$2/who/$me"
    if [ -z "$(ls "$2/who")" ]; then
        if [ -e "$1" ]; then
            pre="$2/pre"
            [ -e "$pre" ] || pre=/dev/null
            if [ ! -e "$2/post" ] || cmp -s "$2/post" "$1"; then
                cat "$pre" >"$2/new"
            elif ! without "$pre" "$2/post" "$1" >"$2/new"; then
                cat "$1" >"$2/new"
                say changed "$1"
            fi
            # Nobody else can tell whether an empty file was there.
            if [ ! -s "$2/new" ] && [ ! -e "$2/pre" ]; then rm -f "$1"; else cat "$2/new" >"$1"; fi
            say lines "$1"
        fi
        rm -rf "$2"
        for one in "${2%/*}"/[0-9]* "${2%/*}"/text-*; do [ ! -d "$one" ] || return 0; done
        rm -rf "${2%/*}"
    fi
}

undo_texts() {
    for each in "$P"/things/*/text-*; do
        [ ! -d "$each" ] || undo_text "$(cat "${each%/*}/path")" "$each"
    done
}

# Note that Bcode is installed next.
begin_program() {
    if [ ! -d "$P/program" ]; then
        rm -rf "$P/program.new"
        mkdir -p "$P/program.new/who"
        [ ! -e "$HOME/.local/lib/bcode" ] || : >"$P/program.new/had-lib"
        ! there "$HOME/.local/bin/bcode" || cp -pP "$HOME/.local/bin/bcode" "$P/program.new/link"
        [ ! -e "$HOME/.local/state/bcode" ] || : >"$P/program.new/had-state"
        [ ! -e "$HOME/.cache/bcode" ] || : >"$P/program.new/had-cache"
        : >"$P/program.new/who/$me"
        mv "$P/program.new" "$P/program"
    fi
    : >"$P/program/who/$me"
    # Bcode makes the last two itself, for what it notes and what it fetched.
    for f in .local/bin .local/lib .local/state .cache; do parents "$HOME/$f/bcode"; done
}

# This computer uses the Bcode that another one, or an earlier run, put here.
use_program() {
    if [ -d "$P/program" ] && [ "$(command -v bcode)" -ef "$HOME/.local/lib/bcode/bcode" ]; then : >"$P/program/who/$me"; fi
}

undo_program() {
    [ -e "$P/program/who/$me" ] || return 0
    rm -f "$P/program/who/$me"
    if [ -n "$(ls "$P/program/who")" ]; then
        say shared "$HOME/.local/lib/bcode"
        return 0
    fi
    if [ "$(readlink "$HOME/.local/bin/bcode")" = ../lib/bcode/bcode ]; then
        rm -f "$HOME/.local/bin/bcode"
        ! there "$P/program/link" || cp -pP "$P/program/link" "$HOME/.local/bin/bcode"
    fi
    if [ ! -e "$P/program/had-lib" ]; then
        if [ -e "$HOME/.local/lib/bcode" ]; then rm -rf "$HOME/.local/lib/bcode"; say gone "$HOME/.local/lib/bcode"; fi
    elif [ -e "$P/program/lib" ]; then
        rm -rf "$HOME/.local/lib/bcode"
        mv "$P/program/lib" "$HOME/.local/lib/bcode"
        say back "$HOME/.local/lib/bcode"
    fi
    # What Bcode makes again by itself. Everything else there is somebody's.
    state="$HOME/.local/state/bcode"
    if [ ! -e "$P/program/had-state" ]; then
        rm -rf "$state/daemon-images" "$state/daemon-image-leases" "$state/daemons" "$state/executable-digests" "$state/derived" "$state/logs"
        rmdir "$state" 2>/dev/null || :
    fi
    [ -e "$P/program/had-cache" ] || rm -rf "$HOME/.cache/bcode"
    rm -rf "$P/program"
}

# Close the record of this computer once all of it is undone. The last one leaves nothing.
leave() {
    rm -f "$P/owners/$me" "$P/sessions/$me" "$P/notes/$me"
    next=$(ls "$P/owners" | head -n 1)
    if [ -n "$next" ]; then
        awk -F '\t' -v me="$me" -v next_one="$next" -v OFS='\t' '$1 == me { $1 = next_one } { print }' \
            "$P/directories" >"$P/directories.new"
        mv "$P/directories.new" "$P/directories"
        return 0
    fi
    made=$(cut -f 2- "$P/directories" | sort -ru)
    if [ -s "$P/older" ]; then
        was=$(cat "$P/older")
        rm -rf "$P"
        # Whoever puts something here later begins with the same doubt.
        mkdir "$P"
        mkdir "$P/owners" "$P/things"
        printf '%s\n' "$was" >"$P/older"
        : >"$P/directories"
        return 0
    fi
    rm -rf "$P"
    rmdir "$d/sign-ins" "$d/credentials" 2>/dev/null || :
    printf '%s\n' "$made" | while IFS= read -r one; do
        if [ -n "$one" ]; then rmdir "$one" 2>/dev/null || :; fi
    done
}

# Tell what the record has of this computer, and who else put something here.
tell_record() {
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
            file) there "$f" && ! is_put "$f" || continue ;;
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
    find "$d" \( -path "$P" -o -path "$d/sign-ins" \) -prune -o ! -type d -print 2>/dev/null |
        while IFS= read -r f; do is_put "$f" || printf '%s\n' "$f"; done
}

# Delete one thing of an earlier Bcode, of the kind $1 and with the path $2, as the user said.
forget_older() {
    case $1 in
    file) rm -f "$2" ;;
    lines)
        printf '[include]\n\tpath = ~/.config/bcode/machine/gitconfig\n' >"$2.bcode-lines"
        if without /dev/null "$2.bcode-lines" "$2" >"$2.bcode-new"; then cat "$2.bcode-new" >"$2"; fi
        grep -vE 'bcode/machine/(gitconfig|environment)' "$2" >"$2.bcode-new" || :
        cat "$2.bcode-new" >"$2"
        rm -f "$2.bcode-new" "$2.bcode-lines" ;;
    sign-in) take_back "$2" ;;
    program)
        if [ "$(readlink "$HOME/.local/bin/bcode")" = ../lib/bcode/bcode ]; then rm -f "$HOME/.local/bin/bcode"; fi
        rm -rf "$2" ;;
    notes)
        older_notes | while IFS= read -r f; do rm -f "$f"; done
        rmdir "$d/credentials" "$d/sign-ins" "$d" 2>/dev/null || : ;;
    esac
}

# Keep in mind only what is left of that.
renew_older() {
    [ -e "$P/older" ] || return 0
    tell_older | sed 's/^older-//' >"$P/older.new"
    mv "$P/older.new" "$P/older"
    if [ -s "$P/older" ] || [ -n "$(ls "$P/owners")" ]; then return 0; fi
    # Nobody has anything here any more.
    rm -rf "$P"
    rmdir "$d/sign-ins" "$d/credentials" 2>/dev/null || :
    rmdir "$d" "${d%/*}" 2>/dev/null || :
}

# Take back the sign-in in the directory $1 with its own script.
take_back() {
    if [ -e "$1/remove" ]; then
        SIGN_IN_DIRECTORY="$1/files" BROKER_DEVICE="$HOME/.config/bcode/auth-broker-device.json" \
            sh "$1/remove" </dev/null >&2 || return 1
    fi
    rm -rf "$1"
}

undo_sign_ins() {
    for f in "$d"/sign-ins/*; do
        [ "$(cat "$f/owner" 2>/dev/null || :)" = "$me" ] || continue
        if take_back "$f"; then say gone "$f"; else say failed "${f##*/}"; fi
    done
}

# These sessions, one word each, are deleted.
forget_sessions() {
    for f in "$@"; do
        grep -vxF -e "$f" "$P/sessions/$me" >"$P/sessions.new" || :
        mv "$P/sessions.new" "$P/sessions/$me"
    done
}
