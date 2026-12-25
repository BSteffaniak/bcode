# Installs the saver with the links in the input, and starts it unless it runs. $ends and $script are
# set before.
set -e
umask 077
d="${XDG_STATE_HOME:-$HOME/.local/state}/bcode/work"
mkdir -p "$d"
cat >"$d/link.new"
mv "$d/link.new" "$d/link"
echo "$ends" >"$d/ends"
printf %s "$script" >"$d/save.new"
mv "$d/save.new" "$d/save"
if ! kill -0 "$(cat "$d/pid" 2>/dev/null || echo none)" 2>/dev/null; then
    nohup sh "$d/save" loop </dev/null >"$d/log" 2>&1 &
    echo $! >"$d/pid"
fi
