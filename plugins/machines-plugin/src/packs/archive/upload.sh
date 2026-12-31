set +x
umask 077
export LC_ALL=C
cd "$work"
trap 'cd; rm -rf -- "$work"' EXIT
mkdir receipts
cat >links
part() {
    set -euo pipefail
    file=$1.tar.zst
    tar --format=posix --pax-option=delete=atime,delete=ctime --no-recursion -C / -cf - \
        --verbatim-files-from --no-unquote -T "lists/$1" | zstd -q -3 --long=27 -f -o "$file"
    hash=$(sha256sum <"$file")
    for wait in 1 5 20 0; do
        if sed -n "$((10#$1))s/.*/url = \"&\"/p" links | curl -q -gfs -K - -T "$file" -o /dev/null; then
            stat -c "$1 %s ${hash%% *}" "$file" >"receipts/$1"
            rm "$file"
            return
        fi
        sleep "$wait"
    done
    exit 255
}
export -f part
printf '%s\n' lists/* | xargs -P "$(nproc)" -I{} bash -c 'part "${1#lists/}"' _ {}
