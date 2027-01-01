set +x
umask 077
export LC_ALL=C
mkdir -p "${arriving%/*}"
# Keep a stable inode: a waiter may already have opened it when we finish.
exec 9>>"$arriving"
flock 9
work=$(mktemp -d "$HOME/.bcode-restore.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
read -r count
deferred=()
for ((i=1; i<=count; i++)); do
    for phase in now later; do
        dir=$work/$phase-$i
        read -r paths parts
        if ((parts == 0)); then continue; fi
        if [[ $phase == later ]]; then deferred+=("$dir"); fi
        mkdir -p "$dir/root"
        for ((j=0; j<paths; j++)); do
            IFS= read -r path
            printf '%s\n' "$path"
        done >"$dir/paths"
        for ((j=1; j<=parts; j++)); do
            IFS= read -r record
            printf '%s\n' "$record" >"$dir/$j.link"
        done
        echo "$parts" >"$dir/count"
    done
    read -r has_repo
    if ((has_repo == 1)); then
        IFS= read -r repo_checkout
        IFS= read -r repo_origin
        printf '%s\n%s\n' "$repo_checkout" "$repo_origin" >"$work/now-$i/repo"
    fi
done

part() {
    set -euo pipefail
    set +x
    read -r hash url <"$1.link"
    rm "$1.link"
    for wait in 1 5 20 0; do
        if printf 'url = "%s"\n' "$url" | curl -q -gfs -K - -o "$1.zst"; then
            printf '%s  %s.zst\n' "$hash" "$1" | sha256sum -c --status - || {
                echo 'machine layer checksum mismatch' >&2; exit 255;
            }
            zstd -q -dc "$1.zst" | tar --no-same-owner -xpf - -C root
            rm "$1.zst"
            return
        fi
        sleep "$wait"
    done
    exit 255
}
# Isolate each layer and apply directory metadata after all its file workers.
unpack() (
    set -euo pipefail
    cd "$1"
    last=$(<count)
    if ((last > 1)); then
        seq 1 "$((last-1))" | xargs -P "$(nproc)" -n1 bash -c 'part "$1"' _
    fi
    part "$last"
)
export -f part unpack
for ((i=1; i<=count; i++)); do unpack "$work/now-$i"; done

# Verify repository origins in staging before touching any live files or deferred batches.
git_cfg_one() {
    local _rc=0 _raw
    _raw=$( _e=0; "$@" 2>/dev/null || _e=$?; printf x; exit "$_e" ) || _rc=$?
    if ((_rc != 0)); then return "$_rc"; fi
    _raw=${_raw%x}
    case $_raw in
    *$'\n') _raw=${_raw%$'\n'} ;;
    *) return 2 ;;
    esac
    case $_raw in
    *$'\n'*) return 2 ;;
    esac
    _val=$_raw
}
check_staged_origin() {
    local src=$1 expected=$2 cfg local_keys key rc actual norm head_ref branch merge_rc _val
    [[ -d $src && ! -L $src && -d $src/.git && ! -L $src/.git ]] || return 1
    cfg=$src/.git/config
    [[ -f $cfg && ! -L $cfg && -f $src/.git/HEAD && ! -L $src/.git/HEAD ]] || return 1
    [[ ! -e $src/.git/config.worktree && ! -L $src/.git/config.worktree ]] || return 1
    [[ ! -e $src/.git/commondir && ! -L $src/.git/commondir ]] || return 1
    [[ ! -e $src/.git/gitdir && ! -L $src/.git/gitdir ]] || return 1
    local_keys=$(GIT_DIR=/dev/null GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 git -C / config --file "$cfg" --no-includes --name-only --list 2>/dev/null) || return 1
    while IFS= read -r key; do
        case $key in
        include.*|includeif.*|extensions.worktreeconfig|core.worktree|url.*.insteadof|url.*.pushinsteadof)
            return 1 ;;
        esac
    done <<<"$local_keys"
    git_cfg_one env GIT_DIR=/dev/null GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 git -C / config --file "$cfg" --no-includes --get-all remote.origin.url || return 1
    actual=$_val
    norm=$actual
    while [[ $norm == */ ]]; do norm=${norm%/}; done
    norm=${norm%.git}
    while [[ $norm == */ ]]; do norm=${norm%/}; done
    [[ $norm == "$expected" ]] || return 1
    [[ $(git -C "$src" rev-parse --is-inside-work-tree 2>/dev/null || :) == true ]] || return 1
    [[ $(git -C "$src" rev-parse --git-dir 2>/dev/null || :) == .git ]] || return 1
    git_cfg_one git -C "$src" config --get-all remote.origin.url || return 1
    [[ $_val == "$actual" ]] || return 1
    rc=0
    head_ref=$(git -C "$src" symbolic-ref --quiet HEAD 2>/dev/null) || rc=$?
    if ((rc == 0)); then
        case $head_ref in
        refs/heads/?*) branch=${head_ref#refs/heads/} ;;
        *) return 1 ;;
        esac
        rc=0
        git_cfg_one git -C "$src" config --get-all "branch.$branch.remote" || rc=$?
        if ((rc == 0)); then
            [[ $_val == origin ]] || return 1
        elif ((rc != 1)); then
            return 1
        fi
        merge_rc=0
        git_cfg_one git -C "$src" config --get-all "branch.$branch.merge" || merge_rc=$?
        if ((merge_rc == 0)); then
            ((rc == 0)) || return 1
            case $_val in
            refs/heads/?*) ;;
            *) return 1 ;;
            esac
        elif ((merge_rc != 1)); then
            return 1
        fi
    elif ((rc == 1)); then
        git -C "$src" rev-parse --verify -q HEAD >/dev/null 2>&1 || return 1
    else
        return 1
    fi
}
bad_origins=()
for ((i=1; i<=count; i++)); do
    dir=$work/now-$i
    [[ -f $dir/repo ]] || continue
    { IFS= read -r checkout; IFS= read -r expected; } <"$dir/repo"
    if ! check_staged_origin "$dir/root$checkout" "$expected"; then
        bad_origins+=("$i")
    fi
done
if ((${#bad_origins[@]})); then
    echo 'machine layer repository origin mismatch' >&2
    printf '%s\norigin-mismatch %s\n' "$mark" "${bad_origins[*]}"
    exit 0
fi

# No live files change until every immediate batch has passed verification.
for ((i=1; i<=count; i++)); do
    dir=$work/now-$i
    while IFS= read -r path; do
        src=$dir/root$path
        # Excluded paths and children of a root already moved are absent.
        [[ -e $src || -L $src ]] || continue
        parent=${path%/*}
        case "$HOME/" in "$path"/*) exit 1 ;; esac
        case "$arriving" in "$path"|"$path"/*) exit 1 ;; esac
        [[ $(realpath -m -- "$parent") == "$parent" ]]
        [[ $(realpath -m -- "$dir/root$parent") == "$dir/root$parent" ]]
        mkdir -p -- "$parent"
        if [[ -e $path || -L $path ]]; then
            old=$(mktemp -d "$work/old.XXXXXXXX")
            mv -T -- "$path" "$old/entry"
        fi
        mv -T -- "$src" "$path"
    done <"$dir/paths"
done

later() {
    set -euo pipefail
    trap 'rm -rf -- "$work"' EXIT
    for dir in "$@"; do
        unpack "$dir"
        while IFS= read -r path; do
            src=$dir/root$path
            [[ -d $src && -d ${path%/*} ]] || continue
            [[ $(realpath -m -- "$src") == "$src" && $(realpath -m -- "$path") == "$path" ]] || continue
            mkdir -p -- "$path"
            find "$src" -mindepth 1 -maxdepth 1 -print0 | while IFS= read -r -d '' entry; do
                mv -nT -- "$entry" "$path/${entry##*/}" || true
            done
        done <"$dir/paths"
    done
}
if ((${#deferred[@]})); then
    export work
    export -f later
    # The worker inherits fd 9. Close our copy without unlocking its copy.
    nohup nice bash -c 'later "$@"' _ "${deferred[@]}" </dev/null >/dev/null 2>&1 &
    trap - EXIT
fi
printf '%s\nok\n' "$mark"
